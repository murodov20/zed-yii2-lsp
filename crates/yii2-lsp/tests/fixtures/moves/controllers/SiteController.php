<?php

namespace app\controllers;

use Yii;
use yii\web\Controller;

class SiteController extends Controller
{
    public $layout = 'main';

    public function actionIndex()
    {
        return $this->render('index');
    }

    public function actionItem()
    {
        return $this->renderPartial('_item', ['id' => 1]);
    }

    public function actionBox()
    {
        return $this->renderAjax('//shared/box');
    }

    public function actionAbout()
    {
        return $this->render('/site/about');
    }

    public function actionContact()
    {
        return $this->render('@app/views/site/contact');
    }

    public function actionPick($flag)
    {
        return $this->render($flag ? 'a' : 'b');
    }

    public function actionMail()
    {
        Yii::$app->mailer->compose('welcome')->send();
    }

    public function actionOld()
    {
        return $this->render('moved-away');
    }
}
