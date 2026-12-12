<?php
namespace frontend\controllers;

use Yii;
use yii\web\Controller;

class SiteController extends Controller
{
    public function actionIndex()
    {
        Yii::$app->cart->clear();
        return $this->render('index');
    }
}
