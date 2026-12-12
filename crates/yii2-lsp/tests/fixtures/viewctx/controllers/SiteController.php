<?php

namespace app\controllers;

use app\models\Post;
use yii\web\Controller;

class SiteController extends Controller
{
    /** @var array Items of the side menu. */
    public $menu = [];

    public function actionIndex()
    {
        $post = new Post();
        return $this->render('index', ['post' => $post, 'title' => 'Home', 'extra' => 1]);
    }

    public function actionCompact()
    {
        $post = new Post();
        $title = 'Compact';
        return $this->render('index', compact('post', 'title'));
    }

    public function actionMissing()
    {
        $post = new Post();
        return $this->render('index', ['title' => 'Missing']);
    }

    public function actionDynamic(array $params)
    {
        return $this->render('index', $params);
    }

    public function actionCard()
    {
        return $this->render('/shared/card', ['post' => new Post()]);
    }

    public function actionCycle()
    {
        return $this->renderPartial('/cycle/a');
    }
}
