<?php

namespace app\controllers;

use app\components\Mailer;
use app\models\Comment;
use app\models\Post;
use Yii;
use yii\web\Controller;

class PostController extends Controller
{
    public function actionView($id)
    {
        $post = Post::find()->where(['id' => $id])->published()->recent()->one();
        $posts = Post::find()->published()->all();
        $found = Post::findOne($id);
        $many = Post::findAll(['status' => 1]);
        $comments = $found->getComments()->all();
        $author = $found->getAuthor()->one();
        $first = Comment::find()->with('post')->one();
        $rows = Comment::find()->asArray()->all();
        $count = Post::find()->countAll();
        $mailer = Yii::createObject(Mailer::class);
        $byName = Yii::createObject('app\components\Mailer');
        $byArray = Yii::createObject(['class' => Mailer::class, 'from' => 'a@b.c']);
        $fromContainer = Yii::$container->get(Mailer::class);
        /** @var Post|null $tagged */
        $tagged = Post::find()->one();
        foreach ($posts as $p) {
            $p->getComments()->one();
        }
        return $this->render('view', ['post' => $post]);
    }
}
